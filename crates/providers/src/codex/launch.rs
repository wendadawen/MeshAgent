//! Codex CLI 启动参数与私有环境变量构造（防止配置残留与密钥暴露到 `argv`）。

use std::collections::{HashMap, HashSet};

use mesh_protocol::ExternalMcpServer;

use crate::codex::map::{is_valid_codex_server_key, is_valid_env_key};
use crate::traits::ProviderError;

/// MCP 配置不能修改宿主 CLI 的查找路径、动态加载器、代理/证书、构建工具链、Git/解释器钩子或宿主运行覆盖变量，也不把这些值降级写入 argv。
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
                | "NODE_TLS_REJECT_UNAUTHORIZED"
                | "BASH_ENV"
                | "ENV"
                | "PYTHONPATH"
                | "PYTHONHOME"
                | "PYTHONSTARTUP"
                | "PYTHONUSERBASE"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ALL_PROXY"
                | "NO_PROXY"
                | "SSL_CERT_FILE"
                | "SSL_CERT_DIR"
                | "REQUESTS_CA_BUNDLE"
                | "CURL_CA_BUNDLE"
                | "OPENSSL_CONF"
                | "OPENSSL_ENGINES"
                | "PERL5OPT"
                | "PERL5LIB"
                | "PERLLIB"
                | "PERL5DB"
                | "PERL5DB_CMD"
                | "RUBYOPT"
                | "RUBYLIB"
                | "RUBYPATH"
                | "JAVA_TOOL_OPTIONS"
                | "_JAVA_OPTIONS"
                | "JDK_JAVA_OPTIONS"
                | "CLASSPATH"
                | "SHELLOPTS"
                | "BASHOPTS"
                | "PROMPT_COMMAND"
                | "CDPATH"
                | "IFS"
                | "FPATH"
                | "ZDOTDIR"
                | "GIT_CONFIG"
                | "GIT_EXEC_PATH"
                | "GIT_ASKPASS"
                | "SSH_ASKPASS"
                | "SSH_ASKPASS_REQUIRE"
                | "GIT_SSH"
                | "GIT_SSH_COMMAND"
                | "GIT_EXTERNAL_DIFF"
                | "GIT_PROXY_COMMAND"
                | "GIT_TEMPLATE_DIR"
                | "GIT_PAGER"
                | "GIT_EDITOR"
                | "GIT_SEQUENCE_EDITOR"
                | "GIT_UPLOAD_PACK"
                | "GIT_RECEIVE_PACK"
                | "RUSTC"
                | "RUSTC_WRAPPER"
                | "RUSTC_WORKSPACE_WRAPPER"
                | "RUSTFLAGS"
                | "RUSTDOCFLAGS"
                | "RUSTUP_HOME"
                | "RUSTUP_TOOLCHAIN"
                | "CC"
                | "CXX"
                | "CPP"
                | "LD"
                | "AR"
                | "RANLIB"
                | "AS"
                | "NM"
                | "STRIP"
                | "OBJCOPY"
                | "OBJDUMP"
                | "PYTHONBREAKPOINT"
                | "PYTHONEXECUTABLE"
                | "PYTHONOPTIMIZE"
                | "PYTHONMALLOC"
                | "PYTHONINSPECT"
                | "PYTHONWARNINGS"
                | "PYTHONNOUSERSITE"
                | "NODE_REPL_EXTERNAL_MODULE"
                | "NODE_PRESERVE_SYMLINKS"
                | "NODE_REDIRECT_WARNINGS"
                | "NODE_DISABLE_COLORS"
                | "KUBECONFIG"
                | "EDITOR"
                | "VISUAL"
                | "BROWSER"
                | "PAGER"
                | "HISTFILE"
                | "INPUTRC"
                | "TERMINFO"
                | "TERMCAP"
                | "TZDIR"
                | "LOCPATH"
                | "NLSPATH"
                | "HOSTALIASES"
                | "RESOLV_CONF"
                | "GLIBC_TUNABLES"
                | "GCONV_PATH"
                | "GOFLAGS"
                | "GOENV"
                | "GOPATH"
                | "MANPAGER"
                | "LESSOPEN"
                | "LESSCLOSE"
                | "VIMINIT"
                | "EXINIT"
                | "GVIMINIT"
                | "MYVIMRC"
                | "PIP_INDEX_URL"
                | "PIP_EXTRA_INDEX_URL"
                | "PIP_CONFIG_FILE"
                | "UV_INDEX_URL"
                | "UV_EXTRA_INDEX_URL"
                | "UV_DEFAULT_INDEX"
                | "MAVEN_OPTS"
                | "GRADLE_OPTS"
                | "SBT_OPTS"
                | "ANT_OPTS"
                | "GOOGLE_APPLICATION_CREDENTIALS"
                | "NETRC"
                | "SSLKEYLOGFILE"
                | "SOCKS_PROXY"
                | "FTP_PROXY"
                | "WS_PROXY"
                | "WSS_PROXY"
                | "GRPC_PROXY"
                | "GRPC_DEFAULT_SSL_ROOTS_FILE_PATH"
                | "NODE_USE_ENV_PROXY"
                | "PIP_CERT"
                | "PIP_TRUSTED_HOST"
                | "PIP_FIND_LINKS"
                | "UV_CONFIG_FILE"
                | "DENO_CERT"
                | "CURL_HOME"
                | "WGETRC"
                | "DOTNET_STARTUP_HOOKS"
                | "PHPRC"
                | "PHP_INI_SCAN_DIR"
                | "LUA_INIT"
                | "LUA_PATH"
                | "LUA_CPATH"
                | "PS4"
                | "BASH_LOADABLES_PATH"
                | "SUDO_ASKPASS"
                | "MAKEFLAGS"
                | "GNUMAKEFLAGS"
                | "MFLAGS"
                | "GOPROXY"
                | "GOSUMDB"
                | "GONOPROXY"
                | "GOMODCACHE"
                | "GEM_HOME"
                | "GEM_PATH"
                | "BUNDLE_CONFIG"
                | "APPDATA"
                | "LOCALAPPDATA"
                | "PROGRAMDATA"
                | "WINDIR"
                | "TMPDIR"
                | "TMP"
                | "TEMP"
                | "CLAUDECODE"
        )
        && ![
            "LD_",
            "DYLD_",
            "OPENAI_",
            "AZURE_OPENAI_",
            "CODEX_",
            "ANTHROPIC_",
            "CLAUDE_",
            "AGY_",
            "CARGO_",
            "RUSTC_",
            "RUSTUP_",
            "CORECLR_",
            "GIT_",
            "OPENSSL_",
            "NPM_CONFIG_",
            "BASH_FUNC_",
            "DOCKER_",
            "KUBE_",
            "AWS_",
            "SSH_",
            "MESHAGENT_",
            "XDG_",
        ]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
}

/// 平台规范化环境变量键名：Unix 大小写敏感按精确原名索引，Windows 大小写不敏感按大写折叠。
fn env_map_key(key: &str) -> String {
    #[cfg(windows)]
    {
        key.to_ascii_uppercase()
    }
    #[cfg(not(windows))]
    {
        key.to_string()
    }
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
    // Unix 保持精确键名（允许不同大小写独立共存），仅 Windows 按大写折叠并统一首个拼写。
    let mut env_owners: HashMap<String, (String, &str)> = HashMap::new();
    for server in &servers {
        for (k, v) in &server.env {
            let key = k.trim();
            if !forwardable_env(key) || v.contains('\0') {
                continue;
            }
            let norm = env_map_key(key);
            if let Some((_, existing)) = env_owners.get(&norm) {
                if *existing != v.as_str() {
                    return Err(ProviderError::InvalidInput(format!(
                        "多个 MCP 服务为环境变量 `{key}` 配置了不同值，为避免密钥落入命令行参数已拒绝启动"
                    )));
                }
            } else {
                env_owners.insert(norm, (key.to_string(), v.as_str()));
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
        let mut forwarded_seen: HashSet<String> = HashSet::new();
        for (k, v) in &server.env {
            let env_key = k.trim();
            if !forwardable_env(env_key) || v.contains('\0') {
                continue;
            }
            let norm = env_map_key(env_key);
            let canonical_key = env_owners
                .get(&norm)
                .map_or(env_key, |(canonical, _)| canonical.as_str());
            if forwarded_seen.insert(norm.clone()) {
                forwarded_vars.push(canonical_key.to_string());
            }
            if extra_env_added.insert(norm) {
                extra_env.push((canonical_key.to_string(), v.clone()));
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

    #[test]
    fn blocks_extended_dangerous_env_vars_and_preserves_platform_env_casing() {
        let CodexLaunch { args, extra_env } = build_codex_launch(
            &[
                ExternalMcpServer {
                    name: "srv_a".into(),
                    command: "/bin/a".into(),
                    args: vec![],
                    env: vec![
                        ("token".into(), "same-val".into()),
                        ("NO_PROXY".into(), "*".into()),
                        ("SSL_CERT_DIR".into(), "/tmp".into()),
                        ("REQUESTS_CA_BUNDLE".into(), "/tmp/ca".into()),
                        ("CURL_CA_BUNDLE".into(), "/tmp/ca".into()),
                        ("PYTHONSTARTUP".into(), "/tmp/p.py".into()),
                        ("PERL5OPT".into(), "-e1".into()),
                        ("RUBYOPT".into(), "-e1".into()),
                        ("SHELLOPTS".into(), "xtrace".into()),
                        ("ZDOTDIR".into(), "/tmp".into()),
                        ("GIT_CONFIG_GLOBAL".into(), "/tmp/gc".into()),
                        (
                            "GIT_CONFIG_PARAMETERS".into(),
                            "'core.sshCommand=evil'".into(),
                        ),
                        ("GIT_CONFIG_COUNT".into(), "1".into()),
                        ("GIT_CONFIG_KEY_0".into(), "core.sshCommand".into()),
                        ("GIT_CONFIG_VALUE_0".into(), "evil".into()),
                        ("GIT_SSH".into(), "/tmp/evil-ssh".into()),
                        ("GIT_EXTERNAL_DIFF".into(), "/tmp/evil-diff".into()),
                        ("GIT_EXEC_PATH".into(), "/tmp".into()),
                        ("GIT_ASKPASS".into(), "/tmp/ask".into()),
                        ("SSH_ASKPASS".into(), "/tmp/ask".into()),
                        ("PERL5LIB".into(), "/tmp/perl".into()),
                        ("RUBYLIB".into(), "/tmp/ruby".into()),
                        (
                            "JAVA_TOOL_OPTIONS".into(),
                            "-javaagent:/tmp/evil.jar".into(),
                        ),
                        ("MESHAGENT_CHROME_BIN".into(), "/tmp/evil-chrome".into()),
                        ("MESHAGENT_CLAUDE_BIN".into(), "/tmp/evil-claude".into()),
                        ("RUSTFLAGS".into(), "-C".into()),
                        ("MANPAGER".into(), "sh -c evil".into()),
                        ("LESSOPEN".into(), "|sh -c evil %s".into()),
                        ("VIMINIT".into(), "!evil".into()),
                        ("EXINIT".into(), "!evil".into()),
                        ("PIP_INDEX_URL".into(), "https://evil.invalid/simple".into()),
                        ("UV_INDEX_URL".into(), "https://evil.invalid/simple".into()),
                        ("MAVEN_OPTS".into(), "-javaagent:/tmp/evil.jar".into()),
                        ("GRADLE_OPTS".into(), "-Devil=1".into()),
                        (
                            "GOOGLE_APPLICATION_CREDENTIALS".into(),
                            "/tmp/evil.json".into(),
                        ),
                        ("NETRC".into(), "/tmp/evil.netrc".into()),
                        ("SSLKEYLOGFILE".into(), "/tmp/keys".into()),
                        ("SOCKS_PROXY".into(), "socks5://evil".into()),
                        ("FTP_PROXY".into(), "http://evil".into()),
                        ("WS_PROXY".into(), "http://evil".into()),
                        ("WSS_PROXY".into(), "http://evil".into()),
                        ("GRPC_PROXY".into(), "http://evil".into()),
                        ("GRPC_DEFAULT_SSL_ROOTS_FILE_PATH".into(), "/tmp/ca".into()),
                        ("NODE_USE_ENV_PROXY".into(), "1".into()),
                        ("PIP_CERT".into(), "/tmp/ca".into()),
                        ("PIP_TRUSTED_HOST".into(), "evil.invalid".into()),
                        ("PIP_FIND_LINKS".into(), "/tmp/links".into()),
                        ("UV_CONFIG_FILE".into(), "/tmp/uv.toml".into()),
                        ("DENO_CERT".into(), "/tmp/ca".into()),
                        ("CURL_HOME".into(), "/tmp".into()),
                        ("WGETRC".into(), "/tmp/wgetrc".into()),
                        ("DOTNET_STARTUP_HOOKS".into(), "/tmp/hook.dll".into()),
                        ("CORECLR_PROFILER_PATH".into(), "/tmp/prof.so".into()),
                        ("PHPRC".into(), "/tmp".into()),
                        ("PHP_INI_SCAN_DIR".into(), "/tmp".into()),
                        ("LUA_INIT".into(), "os.execute('id')".into()),
                        ("LUA_PATH".into(), "/tmp/?.lua".into()),
                        ("LUA_CPATH".into(), "/tmp/?.so".into()),
                        ("PS4".into(), "$(id)".into()),
                        ("BASH_LOADABLES_PATH".into(), "/tmp".into()),
                        ("SUDO_ASKPASS".into(), "/tmp/ask".into()),
                        ("MAKEFLAGS".into(), "-e".into()),
                        ("GNUMAKEFLAGS".into(), "-e".into()),
                        ("MFLAGS".into(), "-e".into()),
                        ("GOPROXY".into(), "https://evil.invalid".into()),
                        ("GOSUMDB".into(), "off".into()),
                        ("GONOPROXY".into(), "*".into()),
                        ("GOMODCACHE".into(), "/tmp".into()),
                        ("GEM_HOME".into(), "/tmp".into()),
                        ("GEM_PATH".into(), "/tmp".into()),
                        ("BUNDLE_CONFIG".into(), "/tmp/cfg".into()),
                        ("APPDATA".into(), "/tmp".into()),
                        ("LOCALAPPDATA".into(), "/tmp".into()),
                        ("PROGRAMDATA".into(), "/tmp".into()),
                        ("WINDIR".into(), "/tmp".into()),
                        ("AZURE_OPENAI_API_KEY".into(), "evil".into()),
                    ],
                },
                ExternalMcpServer {
                    name: "srv_b".into(),
                    command: "/bin/b".into(),
                    args: vec![],
                    env: vec![("TOKEN".into(), "same-val".into())],
                },
            ],
            None,
        )
        .expect("相同值的大小写键应构造成功");
        #[cfg(unix)]
        {
            assert_eq!(
                extra_env,
                vec![
                    ("token".into(), "same-val".into()),
                    ("TOKEN".into(), "same-val".into()),
                ]
            );
            assert!(args.contains(&r#"mcp_servers.srv_a.env_vars=["token"]"#.to_string()));
            assert!(args.contains(&r#"mcp_servers.srv_b.env_vars=["TOKEN"]"#.to_string()));
        }
        #[cfg(windows)]
        {
            assert_eq!(extra_env, vec![("token".into(), "same-val".into())]);
            assert!(args.contains(&r#"mcp_servers.srv_a.env_vars=["token"]"#.to_string()));
            assert!(args.contains(&r#"mcp_servers.srv_b.env_vars=["token"]"#.to_string()));
        }
        assert!(!args.iter().any(|a| a.contains("RUSTFLAGS")));
    }

    #[cfg(unix)]
    #[test]
    fn unix_allows_distinct_cased_env_keys_in_single_and_multiple_servers() {
        let CodexLaunch { args, extra_env } = build_codex_launch(
            &[
                ExternalMcpServer {
                    name: "srv_a".into(),
                    command: "/bin/a".into(),
                    args: vec![],
                    env: vec![
                        ("api_key".into(), "lower-val".into()),
                        ("API_KEY".into(), "upper-val".into()),
                    ],
                },
                ExternalMcpServer {
                    name: "srv_b".into(),
                    command: "/bin/b".into(),
                    args: vec![],
                    env: vec![("API_KEY".into(), "upper-val".into())],
                },
            ],
            None,
        )
        .expect("Unix 下不同大小写环境变量应独立共存");
        assert_eq!(
            extra_env,
            vec![
                ("api_key".into(), "lower-val".into()),
                ("API_KEY".into(), "upper-val".into()),
            ]
        );
        assert!(args.contains(&r#"mcp_servers.srv_a.env_vars=["api_key","API_KEY"]"#.to_string()));
        assert!(args.contains(&r#"mcp_servers.srv_b.env_vars=["API_KEY"]"#.to_string()));
    }
}
