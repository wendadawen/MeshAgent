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

/// 需要从宿主机继承环境中剔除的敏感或冲突变量。
const STRIPPED_ENV_KEYS: &[&str] = &[
    "CURSOR_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
];

/// 当账号注入自定义代理或隔离目录时，需要同步清理的宿主机覆盖变量。
const PROXY_ENV_KEYS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

const ISOLATED_BASE_KEYS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "CURSOR_CONFIG_DIR",
];

/// 短命令执行输出。
pub(crate) struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// 按“显式环境变量覆盖 → `~/.local/bin` → 扩展后的 `PATH`”顺序定位可执行文件。
pub(crate) fn find_binary(env_override: Option<&str>, candidates: &[&str]) -> Option<PathBuf> {
    if let Some(key) = env_override
        && let Some(raw) = std::env::var_os(key)
    {
        let path = PathBuf::from(raw);
        if is_executable(&path) {
            return Some(path);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let local_bin = PathBuf::from(home).join(".local/bin");
        for name in candidates {
            let candidate = local_bin.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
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

/// 清理宿主机敏感环境变量，补充 `~/.local/bin` 到 `PATH`，再注入隔离环境。
pub(crate) fn configure_command(cmd: &mut Command, extra_env: &[(String, String)]) {
    for key in STRIPPED_ENV_KEYS {
        cmd.env_remove(key);
    }
    let has_proxy_override = extra_env.iter().any(|(k, _)| {
        matches!(
            k.as_str(),
            "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "http_proxy" | "https_proxy"
        )
    });
    if has_proxy_override {
        for key in PROXY_ENV_KEYS {
            cmd.env_remove(key);
        }
    }
    let has_isolated_home = extra_env.iter().any(|(k, _)| {
        matches!(
            k.as_str(),
            "CLAUDE_CONFIG_DIR" | "CODEX_HOME" | "CURSOR_CONFIG_DIR" | "XDG_CONFIG_HOME"
        )
    });
    if has_isolated_home {
        for key in ISOLATED_BASE_KEYS {
            cmd.env_remove(key);
        }
    }
    if let Some(path) = extended_path() {
        cmd.env("PATH", path);
    }
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
}

/// 执行带超时的短命令（如 `--version` / `models` 探测）。
pub(crate) async fn run_short(
    bin: &Path,
    args: &[&str],
    cwd: Option<&Path>,
    extra_env: &[(String, String)],
    time_limit: Duration,
) -> Result<CommandOutput, ProviderError> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    configure_command(&mut cmd, extra_env);
    let mut child = cmd
        .spawn()
        .map_err(|err| ProviderError::Process(format!("启动 {} 失败: {err}", bin.display())))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_task = tokio::spawn(read_optional(stdout, CAPTURE_LIMIT));
    let err_task = tokio::spawn(read_optional(stderr, CAPTURE_LIMIT));
    let status = match tokio::time::timeout(time_limit, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            kill_and_wait(&mut child).await;
            out_task.abort();
            err_task.abort();
            return Err(ProviderError::Process(format!(
                "等待 {} 失败: {err}",
                bin.display()
            )));
        }
        Err(_) => {
            kill_and_wait(&mut child).await;
            out_task.abort();
            err_task.abort();
            return Err(ProviderError::Process(format!(
                "执行 {} 超时",
                bin.display()
            )));
        }
    };
    let stdout = out_task.await.unwrap_or_default();
    let stderr = err_task.await.unwrap_or_default();
    Ok(CommandOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// 启动带完整标准输入/输出/错误管道的常驻子进程。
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
    configure_command(&mut cmd, extra_env);
    cmd.spawn()
        .map_err(|err| ProviderError::Process(format!("启动 {} 失败: {err}", bin.display())))
}

/// 强制终止并回收子进程，避免残留孤儿或僵尸进程。
pub(crate) async fn kill_and_wait(child: &mut Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

/// 有界读取异步字节流并转为 UTF-8 字符串，防止异常输出撑爆内存。
pub(crate) async fn read_limited<R: AsyncRead + Unpin>(reader: R, limit: usize) -> String {
    let mut buf = Vec::new();
    let _ = reader.take(limit as u64).read_to_end(&mut buf).await;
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
    let Some(home) = std::env::var_os("HOME") else {
        return base;
    };
    let local_bin = PathBuf::from(home).join(".local/bin");
    let mut parts: Vec<PathBuf> = Vec::new();
    if let Some(base) = base.as_deref() {
        parts.extend(std::env::split_paths(base));
    }
    if !parts.iter().any(|part| part == &local_bin) {
        parts.insert(0, local_bin);
    }
    std::env::join_paths(parts).ok()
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
}
