//! OS 子进程基础设施：可执行文件探测、敏感环境变量清理、短命令执行与常驻子进程拉起。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use crate::traits::ProviderError;

const CAPTURE_LIMIT: usize = 256 * 1024;
/// 工具输入/输出原文入库护栏（64K 字符）：完整保留 CLI 原文输出，仅兜底极端异常。
pub(crate) const TOOL_PAYLOAD_GUARD_CHARS: usize = 64 * 1024;

/// 需要从宿主机继承环境中剔除的敏感或冲突变量（覆盖四家 CLI 及主流云厂商凭据/路由覆盖）。
const STRIPPED_ENV_KEYS: &[&str] = &[
    "CURSOR_API_KEY",
    "CURSOR_AUTH_TOKEN",
    "CURSOR_BASE_URL",
    "OPENAI_API_KEY",
    "OPENAI_ORG_ID",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT",
    "OPENAI_API_BASE",
    "CODEX_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "AZURE_OPENAI_ENDPOINT",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
    "AWS_BEARER_TOKEN_BEDROCK",
    "GEMINI_API_KEY",
    "GEMINI_API_BASE_URL",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
];

/// 统一清理宿主机中转地址与配置目录覆盖，避免意外继承宿主机 shell 环境变量。
const ISOLATED_BASE_KEYS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "CURSOR_CONFIG_DIR",
    "AGY_CONFIG_DIR",
    "GEMINI_CLI_HOME",
];

/// 禁止受管 CLI 子进程在后台静默自更新或发出非必要遥测流量（避免拖慢首字）。
const QUIET_CLI_ENV: &[(&str, &str)] = &[
    ("DISABLE_AUTOUPDATER", "1"),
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
    if let Some(key) = env_override
        && let Some(raw) = std::env::var_os(key)
    {
        let path = PathBuf::from(raw);
        if is_executable(&path) {
            return Some(path);
        }
    }
    let path_var = extended_path()?;
    for dir in std::env::split_paths(&path_var) {
        for name in candidates {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// 清理宿主机敏感环境变量，补充 `~/.local/bin` 到 `PATH`，再注入额外环境变量。
pub(crate) fn configure_command(cmd: &mut Command, extra_env: &[(String, String)]) {
    for key in STRIPPED_ENV_KEYS {
        cmd.env_remove(key);
    }
    for key in ISOLATED_BASE_KEYS {
        cmd.env_remove(key);
    }
    if let Some(path) = extended_path() {
        cmd.env("PATH", path);
    }
    for (key, value) in QUIET_CLI_ENV {
        cmd.env(key, value);
    }
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
}

/// 探测 CLI 版本号（四家厂商共用）。
pub(crate) async fn probe_cli_version(bin: &Path, time_limit: Duration) -> Option<String> {
    match run_short(bin, &["--version"], None, time_limit).await {
        Ok(out) if out.success => first_non_empty_line(&out.stdout, 120)
            .or_else(|| first_non_empty_line(&out.stderr, 120)),
        _ => None,
    }
}

/// 执行带超时的短命令（如 `--version` / `models` 探测），独立进程组隔离且整体受超时约束。
pub(crate) async fn run_short(
    bin: &Path,
    args: &[&str],
    cwd: Option<&Path>,
    time_limit: Duration,
) -> Result<CommandOutput, ProviderError> {
    run_short_with_stdin(bin, args, cwd, None, time_limit).await
}

/// 执行带超时与可选有界 stdin 投喂的短命令（独立进程组、`kill_on_drop`、`CAPTURE_LIMIT` 上限）。
pub(crate) async fn run_short_with_stdin(
    bin: &Path,
    args: &[&str],
    cwd: Option<&Path>,
    stdin_payload: Option<&[u8]>,
    time_limit: Duration,
) -> Result<CommandOutput, ProviderError> {
    use tokio::io::AsyncWriteExt;

    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    configure_command(&mut cmd, &[]);
    let mut child = cmd
        .spawn()
        .map_err(|err| ProviderError::Process(format!("启动 {} 失败: {err}", bin.display())))?;
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_task = tokio::spawn(read_optional(stdout, CAPTURE_LIMIT));
    let err_task = tokio::spawn(read_optional(stderr, CAPTURE_LIMIT));
    let wait_all = async {
        if let (Some(bytes), Some(mut pipe)) = (stdin_payload, stdin.take()) {
            let _ = pipe.write_all(bytes).await;
            let _ = pipe.shutdown().await;
        }
        let status = child.wait().await?;
        let out = out_task.await.unwrap_or_default();
        let err = err_task.await.unwrap_or_default();
        Ok::<_, std::io::Error>((status, out, err))
    };
    let (status, stdout, stderr) = match tokio::time::timeout(time_limit, wait_all).await {
        Ok(Ok(triple)) => triple,
        Ok(Err(err)) => {
            kill_and_wait(&mut child).await;
            return Err(ProviderError::Process(format!(
                "等待 {} 失败: {err}",
                bin.display()
            )));
        }
        Err(_) => {
            kill_and_wait(&mut child).await;
            return Err(ProviderError::Process(format!(
                "执行 {} 超时",
                bin.display()
            )));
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
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    configure_command(&mut cmd, extra_env);
    cmd.spawn()
        .map_err(|err| ProviderError::Process(format!("启动 {} 失败: {err}", bin.display())))
}

/// 进程组级优雅转强杀（`SIGTERM` 宽限 → `SIGKILL` 兜底清空整棵子孙进程树），杜绝孤儿与僵尸进程。
pub(crate) async fn kill_and_wait(child: &mut Child) {
    #[cfg(unix)]
    let pgid = child.id();

    #[cfg(unix)]
    if let Some(pgid) = pgid {
        signal_process_group(pgid, "TERM").await;
        if tokio::time::timeout(Duration::from_millis(400), child.wait())
            .await
            .is_ok()
        {
            // 即便直接子进程已优雅退出，仍补发 SIGKILL 清理同进程组残留的孤儿孙进程。
            signal_process_group(pgid, "KILL").await;
            return;
        }
        signal_process_group(pgid, "KILL").await;
    }

    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

#[cfg(unix)]
async fn signal_process_group(pgid: u32, signal: &str) {
    if pgid == 0 {
        return;
    }
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        Command::new("/bin/kill")
            .args(["-s", signal, &format!("-{pgid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await;
}

/// 有界捕获异步字节流并在超限后继续排空到 sink，防止提前关闭管道向健康 CLI 触发 SIGPIPE。
pub(crate) async fn read_limited<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < limit {
                    let take = n.min(limit - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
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

pub(crate) fn first_non_empty_line(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned = strip_noise(raw);
    let line = cleaned
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let text = truncate_chars(line, max_chars);
    if text.is_empty() { None } else { Some(text) }
}

async fn read_optional<R: AsyncRead + Unpin>(reader: Option<R>, limit: usize) -> String {
    match reader {
        Some(reader) => read_limited(reader, limit).await,
        None => String::new(),
    }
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

fn extended_path() -> Option<OsString> {
    let base = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut parts: Vec<PathBuf> = Vec::new();
    // 顺序：`~/.local/bin` → 宿主机已有 `PATH` → 桌面图形启动常缺失的包管理器/nvm 兜底目录。
    if let Some(home) = home.as_deref() {
        parts.push(home.join(".local/bin"));
    }
    if let Some(base) = base.as_deref() {
        for dir in std::env::split_paths(base) {
            if !parts.contains(&dir) {
                parts.push(dir);
            }
        }
    }
    #[cfg(unix)]
    for sys in ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"] {
        let dir = PathBuf::from(sys);
        if dir.is_dir() && !parts.contains(&dir) {
            parts.push(dir);
        }
    }
    if let Some(home) = home.as_deref() {
        for dir in collect_extra_bin_dirs(home) {
            if !parts.contains(&dir) {
                parts.push(dir);
            }
        }
    }
    std::env::join_paths(parts).ok()
}

/// 收集桌面端图形启动时常缺失的 CLI 安装目录（nvm、npm、volta、fnm、cargo 等）。
fn collect_extra_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for rel in [
        ".cargo/bin",
        ".bun/bin",
        ".npm-global/bin",
        ".volta/bin",
        ".fnm/current/bin",
        ".nvm/current/bin",
    ] {
        let candidate = home.join(rel);
        if candidate.is_dir() && !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    if let Some(nvm_bin) = latest_nvm_node_bin(home)
        && !dirs.contains(&nvm_bin)
    {
        dirs.push(nvm_bin);
    }
    dirs
}

/// 在 `~/.nvm/versions/node/` 中选取版本号最新的 `bin` 目录，兼容 macOS 桌面端脱离 Shell 启动。
fn latest_nvm_node_bin(home: &Path) -> Option<PathBuf> {
    let root = home.join(".nvm/versions/node");
    let entries = std::fs::read_dir(root).ok()?;
    let mut versions: Vec<(Vec<u32>, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let bin = entry.path().join("bin");
            if !bin.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let key: Vec<u32> = name
                .trim_start_matches(['v', 'V'])
                .split('.')
                .map(|part| part.parse::<u32>().unwrap_or(0))
                .collect();
            Some((key, bin))
        })
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions.into_iter().next().map(|(_, bin)| bin)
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

    #[test]
    fn strip_noise_removes_ansi_and_zero_width() {
        assert_eq!(
            strip_noise("\u{feff}\u{1b}[32mhello\u{1b}[0m\u{200b}"),
            "hello"
        );
    }

    #[test]
    fn collect_extra_bin_dirs_picks_newest_nvm_version() {
        let dir = std::env::temp_dir().join(format!("mesh-path-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let old_bin = dir.join(".nvm/versions/node/v18.20.0/bin");
        let new_bin = dir.join(".nvm/versions/node/v22.14.0/bin");
        let cargo_bin = dir.join(".cargo/bin");
        assert!(std::fs::create_dir_all(&old_bin).is_ok());
        assert!(std::fs::create_dir_all(&new_bin).is_ok());
        assert!(std::fs::create_dir_all(&cargo_bin).is_ok());

        let found = collect_extra_bin_dirs(&dir);
        assert!(found.contains(&cargo_bin));
        assert!(found.contains(&new_bin));
        assert!(!found.contains(&old_bin));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
