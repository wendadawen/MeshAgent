//! OS 子进程基础设施：可执行文件探测、运行期环境整理、短命令执行与常驻子进程拉起。

use mesh_execution::agent_search_path;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use crate::traits::ProviderError;

const CAPTURE_LIMIT: usize = 256 * 1024;
/// 工具输入/输出原文入库护栏（64K 字符）：完整保留 CLI 原文输出，仅兜底极端异常。
pub(crate) const TOOL_PAYLOAD_GUARD_CHARS: usize = 64 * 1024;

/// 需要清理的嵌套会话标记变量（避免子进程误判已处于嵌套 CLI 内）；账号、凭据与代理配置交由宿主机 CLI 自行管理。
const STRIPPED_ENV_KEYS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
];

/// 禁止受管 CLI 子进程在后台静默自更新或发出非必要遥测流量（避免拖慢首字）。
const QUIET_CLI_ENV: &[(&str, &str)] = &[
    ("DISABLE_AUTOUPDATER", "1"),
    ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("DO_NOT_TRACK", "1"),
];

/// 短命令执行输出。
pub(crate) struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// 按“显式环境变量覆盖 → 扩展后的 `PATH`（以 `~/.local/bin` 居首）”顺序定位可执行文件。
pub(crate) fn find_binary(env_override: Option<&str>, candidates: &[&str]) -> Option<PathBuf> {
    #[cfg(windows)]
    let extensions = std::env::var("PATHEXT")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
    let resolve = |candidate: PathBuf| {
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        for ext in extensions
            .split(';')
            .map(str::trim)
            .filter(|e| e.starts_with('.'))
        {
            let mut path = candidate.clone().into_os_string();
            path.push(ext);
            let path = PathBuf::from(path);
            if is_executable(&path) {
                return Some(path);
            }
        }
        None
    };
    if let Some(path) = env_override
        .and_then(std::env::var_os)
        .map(PathBuf::from)
        .and_then(resolve)
    {
        return Some(path);
    }
    let path_var = agent_search_path()?;
    std::env::split_paths(&path_var)
        .find_map(|dir| candidates.iter().find_map(|name| resolve(dir.join(name))))
}

/// 清理嵌套标记变量，补充 `~/.local/bin` 到 `PATH`，注入静默开关与额外环境变量。
pub(crate) fn configure_command(cmd: &mut Command, extra_env: &[(String, String)]) {
    for key in STRIPPED_ENV_KEYS {
        cmd.env_remove(key);
    }
    if let Some(path) = agent_search_path() {
        cmd.env("PATH", path);
    }
    for (key, value) in QUIET_CLI_ENV {
        cmd.env(key, value);
    }
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
}

/// 探测 CLI 版本号（各 CLI 驱动共用）。
pub(crate) async fn probe_cli_version(bin: &Path, time_limit: Duration) -> Option<String> {
    match run_short(bin, &["--version"], time_limit).await {
        Ok(out) if out.success => first_non_empty_line(&out.stdout, 120)
            .or_else(|| first_non_empty_line(&out.stderr, 120)),
        _ => None,
    }
}

/// 短命令子进程取消回收护栏：外层超时或 Future 被提前 `drop` 时仍回收整棵子进程树。
struct ShortChildGuard {
    child: Option<Child>,
    children: Option<mesh_execution::Children>,
}

impl ShortChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            children: None,
        }
    }

    fn disarm(&mut self) {
        self.child = None;
        self.children = None;
    }

    async fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            let children = self.children.take();
            mesh_execution::terminate_with_turn(&mut child, children.as_ref()).await;
        }
    }
}

impl Drop for ShortChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let children = self.children.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                mesh_execution::terminate_with_turn(&mut child, children.as_ref()).await;
            });
        } else {
            if let Some(pid) = child.id().filter(|p| *p > 1 && *p <= i32::MAX as u32) {
                mesh_execution::kill_process_group_now(pid);
            }
            let _ = child.start_kill();
        }
    }
}

/// 执行带超时的短命令（如 `--version` / `models` / `auth status`），独立进程组隔离，
/// 内联 `try_join!` 读流并在超时或外层取消时完整回收整棵子进程树。
pub(crate) async fn run_short(
    bin: &Path,
    args: &[&str],
    time_limit: Duration,
) -> Result<CommandOutput, ProviderError> {
    let mut cmd = mesh_execution::agent_command(bin, Path::new("."));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_command(&mut cmd, &[]);
    let mut child = cmd
        .spawn()
        .map_err(|err| ProviderError::Process(format!("启动 {} 失败: {err}", bin.display())))?;
    let pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let mut guard = ShortChildGuard::new(child);

    let deadline = tokio::time::Instant::now() + time_limit;
    guard.children = tokio::time::timeout_at(deadline, mesh_execution::Children::capture(pid))
        .await
        .ok()
        .flatten();

    let wait_all = async {
        let Some(child_ref) = guard.child.as_mut() else {
            return Err(std::io::Error::other("短命令子进程句柄丢失"));
        };
        tokio::try_join!(
            child_ref.wait(),
            read_optional(stdout_pipe, CAPTURE_LIMIT),
            read_optional(stderr_pipe, CAPTURE_LIMIT),
        )
    };
    let (status, stdout, stderr) = match tokio::time::timeout_at(deadline, wait_all).await {
        Ok(Ok(triple)) => {
            guard.disarm();
            triple
        }
        failure => {
            guard.terminate().await;
            let detail = match failure {
                Ok(Err(err)) => format!("等待 {} 失败: {err}", bin.display()),
                _ => format!("执行 {} 超时", bin.display()),
            };
            return Err(ProviderError::Process(detail));
        }
    };
    Ok(CommandOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// 启动带完整标准输入/输出/错误管道的常驻子进程（Unix 独立进程组，便于回收整棵孙进程树）。
pub(crate) fn spawn_piped(
    bin: &Path,
    args: &[String],
    cwd: &Path,
    extra_env: &[(String, String)],
) -> Result<Child, ProviderError> {
    let mut cmd = mesh_execution::agent_command(bin, cwd);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_command(&mut cmd, extra_env);
    cmd.spawn()
        .map_err(|err| ProviderError::Process(format!("启动 {} 失败: {err}", bin.display())))
}

/// 有界捕获异步字节流并在超限后继续排空到 sink，防止提前关闭管道向健康 CLI 触发 SIGPIPE。
async fn read_optional<R: AsyncRead + Unpin>(
    reader: Option<R>,
    limit: usize,
) -> std::io::Result<String> {
    let Some(mut reader) = reader else {
        return Ok(String::new());
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let take = n.min(limit.saturating_sub(buf.len()));
        buf.extend_from_slice(&chunk[..take]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub(crate) fn utf8_path(path: &Path) -> Result<String, ProviderError> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| ProviderError::InvalidInput("工作目录包含非法 UTF-8 字符".into()))
}

/// 去除 ANSI 转义、BOM 与零宽字符。
pub(crate) fn strip_noise(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            skip_escape(&mut chars);
            continue;
        }
        if matches!(
            ch,
            '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{2060}'
        ) {
            continue;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn first_non_empty_line(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned = strip_noise(raw);
    let line = cleaned
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let text = truncate_chars(line, max_chars);
    if text.is_empty() { None } else { Some(text) }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => {
            for ch in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    break;
                }
            }
        }
        Some(']') => {
            while let Some(ch) = chars.next() {
                if ch == '\u{7}' {
                    break;
                }
                if ch == '\u{1b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        Some(_) | None => {}
    }
}

/// 脱敏 CLI 错误输出中可能回显的外部 MCP 环境变量密钥值，避免泄露给日志或非管理员客户端。
pub(crate) fn redact_mcp_secrets(
    text: &str,
    mcp_servers: &[mesh_protocol::ExternalMcpServer],
) -> String {
    let mut out = text.to_owned();
    for server in mcp_servers {
        for (_, val) in &server.env {
            let trimmed = val.trim();
            if trimmed.len() >= 4 {
                out = out.replace(trimmed, "***");
            }
        }
    }
    out
}

/// 仅当前用户可读（`0o600`）的临时文件句柄，随 `Drop` 自动清理，避免密钥经命令行 `argv` 暴露。
pub(crate) struct PrivateTempFile {
    path: PathBuf,
}

impl PrivateTempFile {
    pub(crate) fn create(prefix: &str, ext: &str, contents: &str) -> Result<Self, ProviderError> {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("{prefix}-{}.{ext}", uuid::Uuid::new_v4()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|err| ProviderError::Process(format!("创建私有临时配置文件失败: {err}")))?;
        if let Err(err) = file.write_all(contents.as_bytes()) {
            let _ = std::fs::remove_file(&path);
            return Err(ProviderError::Process(format!(
                "写入私有临时配置文件失败: {err}"
            )));
        }
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn capture_keeps_the_prefix_while_draining_the_whole_pipe() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, reader) = tokio::io::duplex(4);
        let feed = async move {
            writer.write_all(b"123456789").await.unwrap();
        };
        let capture = read_optional(Some(reader), 3);
        let (_, out) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(feed, capture)
        })
        .await
        .unwrap();
        assert_eq!(out.unwrap(), "123");
    }

    #[test]
    fn strip_noise_removes_ansi_and_zero_width() {
        assert_eq!(
            strip_noise("\u{feff}\u{1b}[32mhello\u{1b}[0m\u{200b}"),
            "hello"
        );
    }

    #[test]
    fn configure_command_only_strips_nesting_markers_and_preserves_host_auth() {
        let mut cmd = Command::new("echo");
        configure_command(&mut cmd, &[("CUSTOM_FLAG".into(), "1".into())]);
        let envs: Vec<(String, Option<String>)> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for key in STRIPPED_ENV_KEYS {
            assert!(
                envs.iter().any(|(k, v)| k == key && v.is_none()),
                "必须清理嵌套会话环境变量: {key}"
            );
        }
        assert!(!envs.iter().any(|(k, _)| matches!(
            k.as_str(),
            "OPENAI_API_KEY"
                | "ANTHROPIC_BASE_URL"
                | "ANTHROPIC_API_KEY"
                | "ANTHROPIC_AUTH_TOKEN"
                | "CLAUDE_CONFIG_DIR"
        )));
        assert!(
            envs.iter()
                .any(|(k, v)| k == "DO_NOT_TRACK" && v.as_deref() == Some("1"))
        );
        assert!(
            envs.iter()
                .any(|(k, v)| k == "AGY_CLI_DISABLE_AUTO_UPDATE" && v.as_deref() == Some("true"))
        );
        assert!(
            envs.iter()
                .any(|(k, v)| k == "CUSTOM_FLAG" && v.as_deref() == Some("1"))
        );
    }
}
